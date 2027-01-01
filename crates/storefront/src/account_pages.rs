//! Login, a new account and the customer's orders.
use crate::forms::{self, Form};
use crate::problem::{Done, Problem};
use crate::visit::LOGIN;
use crate::{Shop, Visit};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use magento::json;
use std::sync::Arc;

const ACCOUNT: &str = "/customer/account";
const CREATE: &str = "/customer/account/create";

pub fn routes() -> Router<Arc<Shop>> {
    Router::new()
        .route(ACCOUNT, get(account))
        .route("/customer/account/", get(account))
        .route(LOGIN, get(login_form).post(login))
        .route(CREATE, get(register_form).post(register))
        .route("/customer/account/logout", post(logout))
}

async fn account(mut visit: Visit) -> Done {
    let accounts = visit.accounts()?;
    if visit.by.token.is_none() {
        return Ok(visit.go(LOGIN));
    }
    match accounts.get(&visit.who()).await {
        Ok(customer) => {
            visit
                .page("account.html", json!({"customer": customer}))
                .await
        }
        // Magento does not know the token any more
        Err(problem) if problem.is_login() => {
            visit.by.forget();
            Ok(visit.go(LOGIN))
        }
        Err(problem) => Err(problem),
    }
}

async fn login_form(visit: Visit) -> Done {
    form_or_account(visit, "login.html").await
}

async fn register_form(visit: Visit) -> Done {
    form_or_account(visit, "register.html").await
}

async fn form_or_account(visit: Visit, name: &str) -> Done {
    visit.accounts()?;
    if visit.by.token.is_some() {
        return Ok(visit.go(ACCOUNT));
    }
    visit.page(name, json!({"form": {}})).await
}

async fn login(mut visit: Visit, axum::Form(form): axum::Form<Form>) -> Done {
    match sign_in(&mut visit, &form).await {
        Ok(()) => {
            let to = if form.get("next").is_some_and(|next| next == "checkout")
                && visit.by.quantity > 0
            {
                "/checkout"
            } else {
                ACCOUNT
            };
            Ok(visit.go(to))
        }
        Err(problem) => again(visit, "login.html", form, problem).await,
    }
}

async fn register(mut visit: Visit, axum::Form(form): axum::Form<Form>) -> Done {
    let registered = async {
        let customer = json!({"firstname": forms::text(&form, "firstname", 255)?, "lastname": forms::text(&form, "lastname", 255)?,
                              "email": forms::email(&form)?, "password": password(&form)?});
        visit.accounts()?.register(customer, &visit.by.store).await
    };
    if let Err(problem) = registered.await {
        return again(visit, "register.html", form, problem).await;
    }
    match sign_in(&mut visit, &form).await {
        Ok(()) => Ok(visit.go(ACCOUNT)),
        Err(Problem::Refused { .. }) => {
            visit.by.say(
                "Your account is ready. Confirm it with the link in our e-mail, then log in.",
                "good",
            );
            Ok(visit.go(LOGIN))
        }
        Err(problem) => Err(problem),
    }
}

async fn sign_in(visit: &mut Visit, form: &Form) -> Done<()> {
    let (email, password) = (forms::email(form)?.to_string(), password(form)?.to_string());
    visit.login(&email, &password).await
}

/// As it was typed: a password may begin or end with a space.
fn password(form: &Form) -> Done<&str> {
    form.get("password")
        .map(String::as_str)
        .filter(|password| !password.is_empty() && password.len() <= 256)
        .ok_or_else(|| Problem::refused("Check the password."))
}

/// The form again, with what Magento said and without the password.
async fn again(mut visit: Visit, name: &str, mut form: Form, problem: Problem) -> Done {
    let Problem::Refused { message, .. } = problem else {
        return Err(problem);
    };
    visit.by.say(&message, "error");
    form.remove("password");
    visit
        .page_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            name,
            json!({"form": form}),
        )
        .await
}

async fn logout(mut visit: Visit) -> Done {
    visit.logout().await;
    Ok(visit.go("/"))
}
